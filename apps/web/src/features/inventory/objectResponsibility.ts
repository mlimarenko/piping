import { apiClient, unwrap } from "@/shared/api/client";
import type { components } from "@/shared/api/schema.gen";

export type OwnerSummary = components["schemas"]["OwnerSummary"];
export type ContactAssignmentSummary =
  components["schemas"]["ContactAssignmentSummary"];
export type ObjectResponsibilityResponse =
  components["schemas"]["ObjectResponsibilityResponse"];
export type ContactPriority = "primary" | "secondary" | "tertiary" | "inactive";

export async function getObjectResponsibility(
  objectType: string,
  objectId: string,
): Promise<ObjectResponsibilityResponse> {
  return unwrap(
    await apiClient.GET("/api/v1/inventory/responsibility", {
      params: {
        query: {
          object_type: objectType,
          object_id: objectId,
        },
      },
    }),
  );
}

export async function setObjectOwner(body: {
  object_type: string;
  object_id: string;
  owner_id: string | null;
}): Promise<ObjectResponsibilityResponse> {
  return unwrap(
    await apiClient.PATCH("/api/v1/inventory/responsibility/owner", {
      body,
    }),
  );
}

export async function addObjectContact(body: {
  object_type: string;
  object_id: string;
  contact_id: string;
  role_id?: string | null;
  priority?: ContactPriority;
}): Promise<ContactAssignmentSummary> {
  return unwrap(
    await apiClient.POST("/api/v1/inventory/responsibility/contacts", {
      body,
    }),
  );
}

export async function deleteObjectContact(id: string): Promise<void> {
  unwrap(
    await apiClient.DELETE("/api/v1/inventory/responsibility/contacts/{id}", {
      params: { path: { id } },
    }),
  );
}
