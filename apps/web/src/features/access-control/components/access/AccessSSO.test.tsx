import { act, fireEvent, screen, waitFor } from "@testing-library/react";
import { render } from "@/test/pageChrome";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { describe, expect, it, vi } from "vitest";
import "@/shared/i18n";
import { AllPermissions } from "@/test/permissions";
import { PermissionsContext } from "@/shared/auth/permissionsContext";
import type { PermissionsValue } from "@/shared/auth/permissionsContext";
import AccessSSO from "./AccessSSO";
import { ApiError } from "@/shared/api/client";

const api = vi.hoisted(() => ({
  getSsoConfig: vi.fn(),
  updateSsoConfig: vi.fn(),
  testSsoConnection: vi.fn(),
}));
vi.mock("@/features/access-control/api", () => api);
vi.mock("@/shared/lib/notifications", () => ({ notify: vi.fn() }));

const ssoConfig = {
  canTestConnection: true,
  enabled: true,
  issuerUrl: "https://identity.example.test",
  clientId: "control-plane",
  redirectUrl: "https://app.example.test/callback",
  scopes: "openid profile",
  groupClaim: "groups",
  provisioningMode: "jit",
  clientSecretEnabled: true,
};

/** Entry-only capabilities, mirroring the server's exact UI entry decisions. */
function entryPermissions(entries: string[]): PermissionsValue {
  return {
    roles: [],
    userId: null,
    scopeKey: "test:permissions",
    isAdmin: false,
    can: (action, resource, scope) =>
      scope === "entry" && entries.includes(`${String(action)}:${String(resource)}`),
    canAny: () => false,
    hasRole: () => false,
  };
}

function renderSso(permissions = <AllPermissions><AccessSSO /></AllPermissions>) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return { ...render(<QueryClientProvider client={client}>{permissions}</QueryClientProvider>), client };
}

describe("SSO configuration form", () => {
  it("keeps a settings draft when only the server probe decision changes", async () => {
    api.getSsoConfig.mockResolvedValue(ssoConfig);
    const { client } = renderSso();
    const issuer = await screen.findByRole("textbox", { name: "Issuer URL" });
    fireEvent.change(issuer, { target: { value: "https://draft.example.test" } });
    api.getSsoConfig.mockResolvedValue({ ...ssoConfig, canTestConnection: false });
    await act(async () => { await client.refetchQueries({ queryKey: ["access", "sso"] }); });
    await waitFor(() => expect(screen.getByRole("button", { name: /test connection/i })).toBeDisabled());
    expect(screen.getByRole("textbox", { name: "Issuer URL" })).toHaveValue("https://draft.example.test");
  });

  it("does not offer a test action when the server only allows reading settings", async () => {
    api.getSsoConfig.mockResolvedValue({ ...ssoConfig, canTestConnection: false });
    renderSso();
    const testButton = await screen.findByRole("button", { name: /test connection/i });
    expect(testButton).toBeDisabled();
    fireEvent.click(testButton);
    expect(api.testSsoConnection).not.toHaveBeenCalled();
    expect(screen.getByRole("button", { name: "Refresh" })).toBeEnabled();
  });

  it("shows a load error instead of a blank editable form", async () => {
    api.getSsoConfig.mockRejectedValue(new Error("Unavailable"));
    renderSso();
    expect(await screen.findByRole("button", { name: "Retry" })).toBeInTheDocument();
    expect(screen.queryByRole("textbox", { name: "Issuer URL" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Save" })).not.toBeInTheDocument();
  });

  it("shows denial instead of cached settings or a blank form on forbidden", async () => {
    api.getSsoConfig.mockRejectedValue(new ApiError({ status: 403, message: "Forbidden" }));
    renderSso();
    expect(await screen.findByText(/Your role doesn't grant|Ваша роль не предоставляет/i)).toBeInTheDocument();
    expect(screen.queryByRole("textbox", { name: "Issuer URL" })).not.toBeInTheDocument();
  });

  it("labels its controls and preserves untouched non-UI configuration on save", async () => {
    api.getSsoConfig.mockResolvedValue(ssoConfig);
    api.updateSsoConfig.mockResolvedValue({});
    renderSso();

    const issuer = await screen.findByRole("textbox", { name: "Issuer URL" });
    expect(screen.getByRole("switch", { name: "Enabled" })).toBeChecked();
    expect(screen.getByRole("textbox", { name: "Redirect URI" })).toHaveAttribute("readonly");
    expect(screen.getByLabelText("Client Secret")).toHaveAttribute("type", "password");
    fireEvent.change(issuer, { target: { value: "https://updated.example.test" } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));

    await waitFor(() => expect(api.updateSsoConfig).toHaveBeenCalledWith(expect.objectContaining({
      issuerUrl: "https://updated.example.test",
      provisioningMode: "jit",
      clientSecretEnabled: true,
    })));
    expect(api.updateSsoConfig.mock.calls[0]?.[0]).not.toHaveProperty("clientSecret");
  });

  it("renders the configuration read-only while keeping read, test and refresh available", async () => {
    api.getSsoConfig.mockResolvedValue(ssoConfig);
    renderSso(
      <PermissionsContext.Provider value={entryPermissions(["READ:KEYCLOAK"])}>
        <AccessSSO />
      </PermissionsContext.Provider>,
    );

    const issuer = await screen.findByRole("textbox", { name: "Issuer URL" });
    expect(issuer).toHaveAttribute("readonly");
    expect(issuer).toHaveValue("https://identity.example.test");
    expect(screen.getByRole("textbox", { name: "Client ID" })).toHaveAttribute("readonly");
    expect(screen.getByRole("textbox", { name: "Scopes" })).toHaveAttribute("readonly");
    expect(screen.getByLabelText("Client Secret")).toHaveAttribute("readonly");
    expect(screen.getByRole("switch", { name: "Enabled" })).toBeDisabled();
    expect(screen.queryByRole("button", { name: "Save" })).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: /test connection/i })).toBeEnabled();
    expect(screen.getByRole("button", { name: "Refresh" })).toBeEnabled();

    fireEvent.change(issuer, { target: { value: "https://changed.example.test" } });
    expect(issuer).toHaveValue("https://identity.example.test");
  });
});
