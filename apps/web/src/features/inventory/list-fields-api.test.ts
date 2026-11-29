import { describe, expect, it, vi } from "vitest";

const get = vi.hoisted(() => vi.fn());
vi.mock("@/shared/api/client", () => ({ apiClient: { GET: get }, unwrap: ({ data }: { data: unknown }) => data }));
import { listInventoryFields } from "./list-fields-api";

describe("listInventoryFields", () => {
  it("requests descriptors for the selected context", async () => {
    const data = { context: "dcim.site", fields: [], ordering: [] };
    get.mockResolvedValue({ data });
    await expect(listInventoryFields("dcim.site")).resolves.toEqual(data);
    expect(get).toHaveBeenCalledWith("/api/v1/inventory/list-fields", { params: { query: { context: "dcim.site" } } });
  });

  it("requests only accepted ordering for the workspace, preserving an explicit empty order", async () => {
    const data = { context: "connections", fields: [], ordering: [] };
    const controller = new AbortController();
    get.mockResolvedValue({ data });

    await expect(listInventoryFields("connections", {
      projection: "ordering", ordering: "[]", signal: controller.signal,
    })).resolves.toEqual(data);
    expect(get).toHaveBeenLastCalledWith("/api/v1/inventory/list-fields", {
      params: { query: { context: "connections", projection: "ordering", ordering: "[]" } },
      signal: controller.signal,
    });
  });
});
