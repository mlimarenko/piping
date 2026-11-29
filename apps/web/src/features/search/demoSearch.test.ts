import { setupServer } from "msw/node";
import { afterAll, beforeAll, describe, expect, it } from "vitest";
import type { components } from "@/shared/api/schema.gen";
import { handlers } from "@/demo/handlers";

type SearchResponse = components["schemas"]["SearchResponse"];

const server = setupServer(...handlers);
const base = `${window.location.origin}/api/v1`;

async function search(path: string): Promise<SearchResponse> {
  return await (await fetch(`${base}/search${path}`)).json() as SearchResponse;
}

beforeAll(() => server.listen({ onUnhandledRequest: "error" }));
afterAll(() => server.close());

describe("demo portal search", () => {
  it("returns every synthetic category in canonical order with an empty inventory idle page", async () => {
    const idle = await search("");
    expect(idle.categories.map((category) => category.category)).toEqual(["inventory", "access", "integrations", "automation", "monitoring"]);
    expect(idle.categories[0]).toMatchObject({ category: "inventory", status: "ok", items: [], total: 0 });
    expect(idle.categories.slice(1).every((category) => category.status === "ok" && category.total === 0)).toBe(true);
  });

  it("keeps the inventory behaviour for q, types and filters", async () => {
    const inventory = await search("?q=Amsterdam&types=dcim.site&categories=inventory");
    const site = inventory.categories[0];
    expect(site?.total).toBeGreaterThan(0);
    expect(site?.items[0]).toMatchObject({
      category: "inventory",
      identity: { kind: "inventory", object: { object_type: "dcim.site" }, connection_target_id: null },
      destination: { kind: "inventory_resource", entity: "dcim.site" },
    });
  });

  it("matches types against canonical tokens only and keeps categories separate", async () => {
    const canonical = await search("?q=Amsterdam&types=dcim.site&categories=inventory");
    expect(canonical.categories.map((category) => category.category)).toEqual(["inventory"]);
    expect(canonical.categories[0]?.total).toBeGreaterThan(0);
    const legacy = await search("?q=Amsterdam&types=device&categories=inventory");
    expect(legacy.categories).toMatchObject([{ category: "inventory", status: "ok", items: [], total: 0 }]);
  });

  it("returns contract-shaped access records for the single dialog", async () => {
    const access = await search("?q=ada&categories=access");
    expect(access.categories).toMatchObject([{
      category: "access",
      status: "ok",
      items: [{ category: "access", identity: { kind: "record", record_type: "access.user", record_id: "demo-access-user-ada" }, destination: { kind: "section", section: "access.users" } }],
    }]);
  });

  it("exposes deterministic unavailable and denied category branches", async () => {
    const partial = await search("?q=unavailable&categories=inventory,integrations");
    expect(partial.categories).toMatchObject([
      { category: "inventory", status: "ok" },
      { category: "integrations", status: "unavailable", items: [], total: 0 },
    ]);
    const denied = await search("?q=denied&categories=access,inventory");
    expect(denied.categories.map((category) => category.category)).toEqual(["inventory"]);
  });
});
