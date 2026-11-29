import { setupServer } from "msw/node";
import createClient from "openapi-fetch";
import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render } from "@/test/pageChrome";
import { AllPermissions } from "@/test/permissions";
import "@/shared/i18n";
import { getSsoConfig, testSsoConnection, updateSsoConfig } from "@/features/access-control/api";
import AccessSSO from "@/features/access-control/components/access/AccessSSO";
import { notify } from "@/shared/lib/notifications";
import { handlers } from "../handlers";
import type { paths } from "@/shared/api/schema.gen";
import type * as ApiClientModule from "@/shared/api/client";

vi.mock("@/shared/api/client", async (original) => {
  const module = await original<typeof ApiClientModule>();
  // Native Node Request needs an origin; browser requests are same-origin.
  const client = createClient<paths>({
    baseUrl: window.location.origin,
    fetch: (request) => globalThis.fetch(request),
  });
  // Mirror the real client's error mapping so a non-2xx keeps the backend message
  // instead of collapsing to the generic unwrap fallback.
  client.use({
    async onResponse({ response }) {
      if (response.ok) return response;
      throw await module.apiErrorFromResponse(response);
    },
  });
  return { ...module, apiClient: client };
});
vi.mock("@/shared/lib/notifications", () => ({ notify: vi.fn() }));

const server = setupServer(...handlers);
beforeAll(() => server.listen({ onUnhandledRequest: "error" }));
afterAll(() => server.close());

// The demo keeps the SSO record in module state for the whole session, so every
// save must be undone: the next test reads the published fixture, not a leftover
// edit. `published` is captured before the first save touches the record.
let published: Awaited<ReturnType<typeof getSsoConfig>>;

async function restorePublished() {
  const { enabled, issuerUrl, clientId, redirectUrl, scopes, groupClaim, provisioningMode, clientSecretEnabled } = published;
  await updateSsoConfig({ enabled, issuerUrl, clientId, redirectUrl, scopes, groupClaim, provisioningMode, clientSecretEnabled });
}

beforeAll(async () => {
  published = await getSsoConfig();
});
afterEach(async () => {
  server.resetHandlers();
  await restorePublished();
});

function renderSso() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return { ...render(
    <QueryClientProvider client={client}>
      <AllPermissions>
        <AccessSSO />
      </AllPermissions>
    </QueryClientProvider>,
  ), client };
}

describe("SSO settings in the demo backend", () => {
  it("loads the settings screen from the demo fixture instead of an error state", async () => {
    const config = await getSsoConfig();
    expect(config.issuerUrl).toMatch(/^https:\/\//);

    renderSso();
    const issuer = await screen.findByRole("textbox", { name: "Issuer URL" });
    expect(issuer).toHaveValue(config.issuerUrl);
    expect(screen.getByRole("textbox", { name: "Client ID" })).toHaveValue(config.clientId);
    // The demo instance signs in locally, so its published SSO record is off.
    expect(screen.getByRole("switch", { name: "Enabled" })).not.toBeChecked();
    expect(screen.queryByRole("button", { name: "Retry" })).not.toBeInTheDocument();
  });

  it("refuses the probe while the demo SSO record is disabled", async () => {
    // The real endpoint answers a VALIDATION_ERROR before contacting anything;
    // the demo must not report a reachable provider for a disabled configuration.
    const response = await fetch("/api/v1/admin/auth/oidc/test-connection", { method: "POST" });
    expect(response.status).toBe(400);
    await expect(response.json()).resolves.toMatchObject({ code: "VALIDATION_ERROR" });

    renderSso();
    await screen.findByRole("textbox", { name: "Issuer URL" });
    fireEvent.click(screen.getByRole("button", { name: /test connection/i }));
    await waitFor(() => expect(vi.mocked(notify)).toHaveBeenCalledWith(
      "error",
      expect.stringMatching(/OIDC is disabled/),
    ));
  });

  it("answers the probe inside the demo once the screen enables and saves it", async () => {
    // MSW runs with `onUnhandledRequest: "error"`, so a probe that left the page
    // would fail here rather than reaching the network.
    renderSso();
    fireEvent.click(await screen.findByRole("switch", { name: "Enabled" }));
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() => expect(screen.getByRole("switch", { name: "Enabled" })).toBeChecked());

    const result = await testSsoConnection();
    expect(result.ok).toBe(true);
    expect(result.message).toContain("no provider contacted");
  });

  it("keeps a save in the session and restores the published fixture afterwards", async () => {
    renderSso();
    const issuer = await screen.findByRole("textbox", { name: "Issuer URL" });
    const edited = "https://idp.example.com/realms/piping-demo-edited";
    fireEvent.change(issuer, { target: { value: edited } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));

    await waitFor(() => expect(screen.getByRole("textbox", { name: "Issuer URL" })).toHaveValue(edited));
    const reread = await getSsoConfig();
    expect(reread.issuerUrl).toBe(edited);
    expect(reread.clientSecret).toBeUndefined();

    await restorePublished();
    expect((await getSsoConfig()).issuerUrl).toBe(published.issuerUrl);
  });

  it("never carries a client secret value in the raw settings response", async () => {
    const response = await fetch("/api/v1/admin/auth/oidc/settings");
    expect(response.status).toBe(200);
    const body = (await response.json()) as Record<string, unknown>;

    expect(body).not.toHaveProperty("client_secret_value");
    expect(JSON.stringify(body)).not.toContain("client_secret_value");
    expect(body.client_secret_state).toEqual({ enabled: true, has_value: true });
  });
});
