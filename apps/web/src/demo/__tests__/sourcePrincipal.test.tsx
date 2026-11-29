import { afterAll, beforeAll, expect, it, vi } from "vitest";
import { setupServer } from "msw/node";
import createClient from "openapi-fetch";
import { screen } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter } from "react-router";
import { render } from "@/test/pageChrome";
import { AllPermissions } from "@/test/permissions";
import "@/shared/i18n";
import { changeAppLanguage } from "@/shared/i18n";
import SyncPage from "@/features/inventory/SyncPage";
import type { paths } from "@/shared/api/schema.gen";
import type * as ApiClientModule from "@/shared/api/client";
import { handlers } from "../handlers";

vi.mock("@/demo/env", () => ({ IS_DEMO: true }));

vi.mock("@/shared/api/client", async (original) => {
  const module = await original<typeof ApiClientModule>();
  const client = createClient<paths>({ baseUrl: window.location.origin, fetch: (request) => globalThis.fetch(request) });
  client.use({ async onResponse({ response }) {
    if (!response.ok) throw await module.apiErrorFromResponse(response);
    return response;
  } });
  return { ...module, apiClient: client };
});

const server = setupServer(...handlers);
beforeAll(() => server.listen({ onUnhandledRequest: "error" }));
afterAll(() => server.close());

it("renders the read-only source identity and rejects updates", async () => {
  const id = "7f1e1b2a-0000-4000-8000-000000000001";
  const url = `/api/v1/providers/${id}/service-principal`;
  const before = await (await fetch(url)).json();
  expect(before.service_principal_id).toBe("7f1e1b2a-0000-4000-8000-000000000030");
  await changeAppLanguage("en");
  render(<QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
    <MemoryRouter><AllPermissions><SyncPage /></AllPermissions></MemoryRouter>
  </QueryClientProvider>);
  expect(await screen.findByText("7f1e1b2a-0000-4000-8000-000000000030")).toBeInTheDocument();
  expect(screen.getByText("7f1e1b2a-0000-4000-8000-000000000031")).toBeInTheDocument();
  expect(screen.getByText("Active")).toBeInTheDocument();
  expect(screen.queryByRole("button", { name: /pause|resume|revoke/i })).not.toBeInTheDocument();
  const patch = await fetch(url, { method: "PATCH", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ status: "disabled" }) });
  expect(patch.status).toBe(403);
  expect(await (await fetch(url)).json()).toEqual(before);
  expect((await fetch("/api/v1/providers/7f1e1b2a-0000-4000-8000-000000000099/service-principal")).status).toBe(404);
});
