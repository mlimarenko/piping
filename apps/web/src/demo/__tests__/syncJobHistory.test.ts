import { setupServer } from "msw/node";
import { afterAll, beforeAll, expect, it } from "vitest";
import { handlers } from "../handlers";

const server = setupServer(...handlers);
const api = `${window.location.origin}/api/v1`;

beforeAll(() => server.listen({ onUnhandledRequest: "error" }));
afterAll(() => server.close());

it("returns an empty history only for a known demo source, with the requested pagination", async () => {
  const providers = await fetch(`${api}/providers`);
  const { items: [provider] } = await providers.json() as { items: Array<{ id: string }> };
  if (!provider) throw new Error("No demo provider");

  const history = await fetch(`${api}/sync/jobs?provider_id=${provider.id}&limit=50&offset=100`);
  expect(history.status).toBe(200);
  expect(await history.json()).toEqual({ items: [], total: 0, limit: 50, offset: 100 });

  const missing = await fetch(`${api}/sync/jobs?provider_id=96d6ecd8-630a-457a-b52b-ad4bab0ada13`);
  expect(missing.status).toBe(404);
  expect(await missing.json()).not.toHaveProperty("total");
});
