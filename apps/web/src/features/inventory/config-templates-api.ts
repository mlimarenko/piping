import { apiClient, unwrap } from "@/shared/api/client";
import type { components } from "@/shared/api/schema.gen";

export type ConfigTemplateEntry = components["schemas"]["ConfigTemplateEntry"];
export type ConfigTemplatePayload =
  components["schemas"]["ConfigTemplatePayload"];
export type HostRenderedConfigResponse =
  components["schemas"]["HostRenderedConfigResponse"];
export type RenderedTemplateOutput =
  components["schemas"]["RenderedTemplateOutput"];

export async function listConfigTemplates(): Promise<ConfigTemplateEntry[]> {
  const res = unwrap(await apiClient.GET("/api/v1/config-templates"));
  return res.items;
}

export async function previewConfigTemplate(body: {
  template_code: string;
  context: Record<string, unknown>;
  output_policy?: string;
}): Promise<RenderedTemplateOutput> {
  return unwrap(
    await apiClient.POST("/api/v1/config-templates/render-preview", {
      body,
    }),
  );
}

export async function getHostRenderedConfig(
  kind: "device" | "virtual-machine",
  id: string,
): Promise<HostRenderedConfigResponse> {
  if (kind === "device") {
    return unwrap(
      await apiClient.GET("/api/v1/inventory/devices/{id}/rendered-config", {
        params: { path: { id } },
      }),
    );
  }
  return unwrap(
    await apiClient.GET(
      "/api/v1/inventory/virtual-machines/{id}/rendered-config",
      {
        params: { path: { id } },
      },
    ),
  );
}
