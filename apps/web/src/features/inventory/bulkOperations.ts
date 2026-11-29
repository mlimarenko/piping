import { apiClient, unwrap } from "@/shared/api/client";
import type { components } from "@/shared/api/schema.gen";

export type BulkCapabilitiesResponse = components["schemas"]["BulkCapabilitiesResponse"];
export type BulkEntityCapability = components["schemas"]["BulkEntityCapability"];
export type BulkFieldPatch = components["schemas"]["BulkFieldPatch"];
export type BulkPatchOp = components["schemas"]["BulkPatchOp"];
export type BulkPatchTarget = components["schemas"]["BulkPatchTarget"];
export type TypedBulkPatchRequest = components["schemas"]["TypedBulkPatchRequest"];
export type BulkOperationReceipt = components["schemas"]["BulkOperationReceiptResponse"];

export type ImportPreflightRequest = components["schemas"]["ImportPreflightRequest"];
export type ImportPlan = components["schemas"]["ImportPlanResponse"];
export type ImportApplyRequest = components["schemas"]["ImportApplyRequest"];
export type ImportReceipt = components["schemas"]["ImportReceiptResponse"];

export async function getBulkCapabilities(): Promise<BulkCapabilitiesResponse> {
  return unwrap(await apiClient.GET("/api/v1/inventory/bulk-mutations/capabilities"));
}

export async function executeTypedBulkPatch(
  body: TypedBulkPatchRequest,
): Promise<BulkOperationReceipt> {
  return unwrap(await apiClient.POST("/api/v1/inventory/bulk-mutations/patch", { body }));
}

export async function getBulkOperation(id: string): Promise<BulkOperationReceipt> {
  return unwrap(
    await apiClient.GET("/api/v1/inventory/bulk-mutations/operations/{id}", {
      params: { path: { id } },
    }),
  );
}

export async function cancelBulkOperation(id: string): Promise<BulkOperationReceipt> {
  return unwrap(
    await apiClient.POST("/api/v1/inventory/bulk-mutations/operations/{id}/cancel", {
      params: { path: { id } },
    }),
  );
}

export async function preflightInventoryImport(
  body: ImportPreflightRequest,
): Promise<ImportPlan> {
  return unwrap(await apiClient.POST("/api/v1/inventory/imports/preflight", { body }));
}

export async function getImportPlan(id: string): Promise<ImportPlan> {
  return unwrap(
    await apiClient.GET("/api/v1/inventory/imports/plans/{id}", {
      params: { path: { id } },
    }),
  );
}

export async function applyImportPlan(
  id: string,
  body: ImportApplyRequest,
): Promise<ImportReceipt> {
  return unwrap(
    await apiClient.POST("/api/v1/inventory/imports/plans/{id}/apply", {
      params: { path: { id } },
      body,
    }),
  );
}

export async function getImportReceipt(id: string): Promise<ImportReceipt> {
  return unwrap(
    await apiClient.GET("/api/v1/inventory/imports/receipts/{id}", {
      params: { path: { id } },
    }),
  );
}

export async function cancelImportReceipt(id: string): Promise<ImportReceipt> {
  return unwrap(
    await apiClient.POST("/api/v1/inventory/imports/receipts/{id}/cancel", {
      params: { path: { id } },
    }),
  );
}
